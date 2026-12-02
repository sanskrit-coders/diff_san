"""Tests for edit-core-comm scanner, surgical block saver, FastAPI routes, and local-diff-san launcher."""

from __future__ import annotations

import http.server
import json
import os
import shutil
import subprocess
import threading
from pathlib import Path

import pytest
from edit_core_comm import core, server
from fastapi.testclient import TestClient


def _git_init_and_commit(repo_dir: Path) -> None:
  subprocess.run(["git", "init"], cwd=repo_dir, check=True, capture_output=True)
  subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo_dir, check=True, capture_output=True)
  subprocess.run(["git", "config", "user.name", "Test"], cwd=repo_dir, check=True, capture_output=True)
  subprocess.run(["git", "add", "."], cwd=repo_dir, check=True, capture_output=True)
  subprocess.run(["git", "commit", "-m", "initial"], cwd=repo_dir, check=True, capture_output=True)


def test_inline_sarva_prastuti_scan_and_surgical_save(tmp_path: Path):
  repo = tmp_path / "vedAH_yajuH"
  folder = repo / "content" / "vaikhAnasaH" / "sarva-prastutiH" / "07"
  folder.mkdir(parents=True)

  f1 = folder / "01.md"
  f1.write_text(
    "+++\ntitle = \"०१\"\n+++\n\n"
    "## 1.1 विष्णु\n\n"
    "<details open><summary>विश्वास-प्रस्तुतिः - ०१ (4/13 व्यत्यस्त-स्वराः)</summary>\n\n"
    "ॐ वि᳓ष्णुः  \nपरमः᳓ पुराणः᳓ ॥\n"
    "</details>\n\n"
    "<details><summary>सर्वाष् टीकाः</summary>\n\n"
    "<details><summary>मूलम्</summary>\n\nॐ विष्णुः परमः ॥\n</details>\n\n"
    "<details><summary>मूलम् - १९४५ (भास्करीयम्)</summary>\n\nविष्णुस्सर्वेषाम् ॥\n</details>\n\n"
    "<details><summary>पद-पाठः (यान्त्रिकः - 4/13 व्यत्यस्त-स्वराः)</summary>\n\n- वि᳓ष्णुः\n</details>\n\n"
    "<details><summary>श्रीनिवास-यज्वा</summary>\n\nव्याप्नोतीति विष्णुः  \nसर्वव्यापकः [[??]] ॥\n</details>\n"
    "</details>\n\n"
    "## 1.2 पुरुषः\n\n"
    "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n"
    "पु᳓रुषः शा᳓श्वतः ॥\n"
    "</details>\n\n"
    "<details><summary>सर्वाष् टीकाः</summary>\n\n"
    "<details><summary>मूलम्</summary>\n\nपुरुषः शाश्वतः ॥\n</details>\n"
    "</details>\n",
    encoding="utf-8",
  )
  _git_init_and_commit(repo)

  data = core.scan_target(str(folder))
  assert len(data["units"]) == 2
  assert data["default_commentaries"] == ["श्रीनिवास-यज्वा"]
  cat_roles = {c["key"]: c["role"] for c in data["catalog"]}
  assert cat_roles["श्रीनिवास-यज्वा"] == "commentary"
  assert cat_roles["मूलम्"] == "mula"
  assert cat_roles["मूलम् - १९४५ (भास्करीयम्)"] == "mula"
  assert cat_roles["पद-पाठः (यान्त्रिकः)"] == "padapatha"

  app = server.create_app(initial_target=str(folder))
  client = TestClient(app)

  # Default filter picks श्रीनिवास-यज्वा and hides मूलम्/पद-पाठः
  ws = client.get("/api/workspace").json()
  assert ws["selected_commentaries"] == ["श्रीनिवास-यज्वा"]
  assert len(ws["units"]) == 2
  assert [b["block_title"] for b in ws["units"][0]["selected_blocks"]] == ["श्रीनिवास-यज्वा"]
  assert ws["units"][1]["selected_blocks"] == []

  # Filter with only_with_comm hides second unit lacking श्रीनिवास-यज्वा
  ws_comm = client.get("/api/workspace", params={"only_with_comm": "true"}).json()
  assert len(ws_comm["units"]) == 1

  # Save edits to VP (preserving trailing two-space hard break!) and श्रीनिवास-यज्वा
  vp_blk = ws["units"][0]["vp_block"]
  comm_blk = ws["units"][0]["selected_blocks"][0]
  res_vp = client.post(
    "/api/save_block",
    json={"block_id": vp_blk["block_id"], "body": "ॐ वि᳓ष्णुः  \nपरमः᳓ पुराणः᳓ स᳓दा ॥"},
  )
  assert res_vp.status_code == 200, res_vp.text
  assert res_vp.json()["saved"] is True

  res_c = client.post(
    "/api/save_block",
    json={"block_id": comm_blk["block_id"], "body": "व्याप्नोतीति विष्णुः  \nसर्वव्यापकः सर्वेश्वरः ॥"},
  )
  assert res_c.status_code == 200, res_c.text
  assert res_c.json()["saved"] is True

  after_txt = f1.read_text(encoding="utf-8")
  assert "ॐ वि᳓ष्णुः  \nपरमः᳓ पुराणः᳓ स᳓दा ॥" in after_txt
  assert "सर्वव्यापकः सर्वेश्वरः ॥" in after_txt
  # Unrelated मूलम्, पद-पाठः, and second unit stay intact verbatim
  assert "विष्णुस्सर्वेषाम् ॥" in after_txt
  assert "- वि᳓ष्णुः" in after_txt
  assert "पु᳓रुषः शा᳓श्वतः ॥" in after_txt

  # External conflict (409) and unbalanced tags (400) protections
  bad_bal = client.post(
    "/api/save_block",
    json={"block_id": comm_blk["block_id"], "body": "<details><summary>broken</summary>unclosed"},
  )
  assert bad_bal.status_code == 400

  f1.write_text(after_txt.replace("सर्वेश्वरः", "ईश्वरः"), encoding="utf-8")
  conflict = client.post(
    "/api/save_block",
    json={"block_id": comm_blk["block_id"], "body": "another edit"},
  )
  assert conflict.status_code == 409

  # Affected files sidebar reflects edited git-dirty file with local-diff-san link
  ws_after = client.get("/api/workspace").json()
  aff_paths = [a["file_path"] for a in ws_after["affected_files"]]
  assert str(f1) in aff_paths
  assert ws_after["affected_files"][0]["local_diff_url"].startswith("/api/open_local_diff?path=")


def test_included_static_blocks_prefill_sync_and_local_diff_links(tmp_path: Path):
  repo = tmp_path / "mahAbhAratam"
  host_dir = repo / "content" / "vyAsaH" / "shlokashaH" / "gItA" / "sarva-prastutiH" / "01"
  host_dir.mkdir(parents=True)

  static_base = repo / "static" / "vyAsaH" / "shlokashaH" / "gItA"
  vp_f = static_base / "saMskRtam" / "vishvAsa-prastutiH" / "01" / "02_dRShTvA.md"
  mula_f = static_base / "saMskRtam" / "mUlam" / "01" / "02_dRShTvA.md"
  shankara_f = static_base / "saMskRtam" / "shankaraH" / "sarvASh_TIkAH" / "01" / "02_dRShTvA.md"
  ramanuja_f = static_base / "saMskRtam" / "rAmAnujaH" / "sarvASh_TIkAH" / "01" / "02_dRShTvA.md"
  eng_f = static_base / "english" / "sarvASh_TIkAH" / "01" / "02_dRShTvA.md"
  sridhara_f = static_base / "saMskRtam" / "shrIdhara-svAmI" / "01" / "02_dRShTvA.md"
  for p in (vp_f, mula_f, shankara_f, ramanuja_f, eng_f, sridhara_f):
    p.parent.mkdir(parents=True, exist_ok=True)

  vp_f.write_text('+++\ntitle = "02"\n+++\n\nदृष्ट्वा तु पाण्डवानीकम् ॥1.2॥\n', encoding="utf-8")
  mula_f.write_text('+++\ntitle = "02"\n+++\n\n<details><summary>मूलम् - प्रसिद्धम्</summary>\n\nदृष्ट्वा तु ॥\n</details>\n', encoding="utf-8")
  shankara_f.write_text(
    '+++\ntitle = "02"\n+++\n\n'
    '<details><summary>शङ्करः - मूलम्</summary>\n\nNa vyAkhyAtam.\n</details>\n\n'
    '<details><summary>रामरायः - २</summary>\n\nरामरायटीका आद्या।\n</details>\n\n'
    '<details><summary>गम्भीरानन्दः</summary>\n\nGambhirananda note.\n</details>\n',
    encoding="utf-8",
  )
  ramanuja_f.write_text(
    '+++\ntitle = "02"\n+++\n\n<details><summary>आदिदेवानन्दः</summary>\n\nRamanuja-Adidevananda.\n</details>\n',
    encoding="utf-8",
  )
  eng_f.write_text(
    '+++\ntitle = "02"\n+++\n\n<details><summary>आदिदेवानन्दः</summary>\n\nEnglish-Adidevananda.\n</details>\n',
    encoding="utf-8",
  )
  sridhara_f.write_text('+++\ntitle = "02"\n+++\n\nश्रीधरव्याख्या ॥\n', encoding="utf-8")

  host_f = host_dir / "02_dRShTvA.md"
  host_f.write_text(
    '+++\ntitle = "02 दृष्ट्वा तु"\n+++\n'
    '<div class="js_include" newlevelforh1="2" title="विश्वास-प्रस्तुतिः" unfilled url="/mahAbhAratam/vyAsaH/shlokashaH/gItA/saMskRtam/vishvAsa-prastutiH/01/02_dRShTvA.md">\n\n'
    '<details open><summary><h2>विश्वास-प्रस्तुतिः …{Loading}…</h2></summary>\n\nदृष्ट्वा तु पाण्डवानीकम् ॥1.2॥\n</details>\n\n</div>\n\n'
    '<div class="js_include collapsed" newlevelforh1="2" title="मूलम्" unfilled url="/mahAbhAratam/vyAsaH/shlokashaH/gItA/saMskRtam/mUlam/01/02_dRShTvA.md">\n\n'
    '<details><summary><h2>मूलम् …{Loading}…</h2></summary>\n<details><summary>मूलम् - प्रसिद्धम्</summary>\n\nदृष्ट्वा तु ॥\n</details>\n</details>\n\n</div>\n\n'
    '<div class="js_include" newlevelforh1="2" title="रामानुजः" unfilled url="/mahAbhAratam/vyAsaH/shlokashaH/gItA/saMskRtam/rAmAnujaH/sarvASh_TIkAH/01/02_dRShTvA.md">\n\n'
    '<details open><summary><h2>रामानुजः …{Loading}…</h2></summary>\n<details><summary>आदिदेवानन्दः</summary>\n\nRamanuja-Adidevananda.\n</details>\n</details>\n\n</div>\n\n'
    '<div class="js_include" newlevelforh1="2" title="शङ्करः" unfilled url="/mahAbhAratam/vyAsaH/shlokashaH/gItA/saMskRtam/shankaraH/sarvASh_TIkAH/01/02_dRShTvA.md">\n\n'
    '<details open><summary><h2>शङ्करः …{Loading}…</h2></summary>\n'
    '<details><summary>शङ्करः - मूलम्</summary>\n\nNa vyAkhyAtam.\n</details>\n\n'
    '<details><summary>रामरायः - २</summary>\n\nरामरायटीका आद्या।\n</details>\n\n'
    '<details><summary>गम्भीरानन्दः</summary>\n\nGambhirananda note.\n</details>\n'
    '</details>\n\n</div>\n\n'
    '<div class="js_include" newlevelforh1="2" title="श्रीधर-स्वामी" unfilled url="/mahAbhAratam/vyAsaH/shlokashaH/gItA/saMskRtam/shrIdhara-svAmI/01/02_dRShTvA.md">\n\n'
    '<details open><summary><h2>श्रीधर-स्वामी …{Loading}…</h2></summary>\n\nश्रीधरव्याख्या ॥\n</details>\n\n</div>\n\n'
    '<div class="js_include" newlevelforh1="2" title="English" unfilled url="/mahAbhAratam/vyAsaH/shlokashaH/gItA/english/sarvASh_TIkAH/01/02_dRShTvA.md">\n\n'
    '<details open><summary><h2>English …{Loading}…</h2></summary>\n<details><summary>आदिदेवानन्दः</summary>\n\nEnglish-Adidevananda.\n</details>\n</details>\n\n</div>\n',
    encoding="utf-8",
  )
  _git_init_and_commit(repo)

  launched_calls: list[tuple[list[str], bool]] = []

  def _fake_launcher(paths, *, open_browser=False, **_kw):
    launched_calls.append((list(paths), open_browser))
    return "http://127.0.0.1:8772/"

  # Point directly to single file host_f
  app = server.create_app(
    initial_target=str(host_f),
    local_diff_launcher=_fake_launcher,
  )
  client = TestClient(app)

  ws = client.get(
    "/api/workspace",
    params=[("comm", "शङ्करः › रामरायः"), ("comm", "English › आदिदेवानन्दः"), ("comm", "श्रीधर-स्वामी")],
  ).json()
  assert len(ws["units"]) == 1
  u = ws["units"][0]
  assert u["vp_block"]["source_file"] == os.path.normpath(vp_f)
  # Selected blocks must follow the caller's exact selected commentary order
  assert [b["filter_key"] for b in u["selected_blocks"]] == [
    "शङ्करः › रामरायः",
    "English › आदिदेवानन्दः",
    "श्रीधर-स्वामी",
  ]
  # Distinct Adi-devananda keys under Ramanuja vs English + शङ्करः - मूलम् treated as commentary (not mula)
  cat_map = {c["key"]: c["role"] for c in ws["catalog"]}
  assert cat_map["रामानुजः › आदिदेवानन्दः"] == "commentary"
  assert cat_map["English › आदिदेवानन्दः"] == "commentary"
  assert cat_map["शङ्करः › शङ्करः - मूलम्"] == "commentary"
  assert cat_map["मूलम् - प्रसिद्धम्"] == "mula"

  # Batch save VP (bare static) + Ramaraya (static_details) + Sridhara (bare static) -> syncs host_f!
  ramaraya_blk = next(b for b in u["selected_blocks"] if b["filter_key"] == "शङ्करः › रामरायः")
  sridhara_blk = next(b for b in u["selected_blocks"] if b["filter_key"] == "श्रीधर-स्वामी")
  batch_resp = client.post(
    "/api/save_blocks",
    json={
      "edits": [
        {"block_id": u["vp_block"]["block_id"], "body": "**दृष्ट्वा** तु पाण्डवानीकम् ॥1.2॥"},
        {"block_id": ramaraya_blk["block_id"], "body": "रामरायटीका परिष्कृता।"},
        {"block_id": sridhara_blk["block_id"], "body": "श्रीधरव्याख्या संशुद्धा ॥"},
      ],
      "sync_prefills": True,
    },
  )
  assert batch_resp.status_code == 200, batch_resp.text
  b_data = batch_resp.json()
  affected = set(b_data["affected_files"])
  assert {str(vp_f), str(shankara_f), str(sridhara_f), str(host_f)}.issubset(affected)

  # Check authoritative files on disk preserved frontmatter and siblings
  assert "**दृष्ट्वा** तु पाण्डवानीकम् ॥1.2॥" in vp_f.read_text(encoding="utf-8")
  sh_txt = shankara_f.read_text(encoding="utf-8")
  assert "रामरायटीका परिष्कृता।" in sh_txt and "Gambhirananda note." in sh_txt
  assert "श्रीधरव्याख्या संशुद्धा ॥" in sridhara_f.read_text(encoding="utf-8")

  # Check host prefill sync updated host_f cleanly with balanced tags
  host_after = host_f.read_text(encoding="utf-8")
  assert "**दृष्ट्वा** तु पाण्डवानीकम् ॥1.2॥" in host_after
  assert "रामरायटीका परिष्कृता।" in host_after
  assert "श्रीधरव्याख्या संशुद्धा ॥" in host_after

  # Verify local-diff-san redirect link & JSON launcher receive affected files
  redir = client.get("/api/open_local_diff", params={"scope": "all"}, follow_redirects=False)
  assert redir.status_code == 302
  assert redir.headers["location"] == "http://127.0.0.1:8772/"
  assert len(launched_calls) == 1 and str(host_f) in launched_calls[0][0] and str(vp_f) in launched_calls[0][0]

  launch_json = client.post("/api/launch_local_diff", json={"scope": "session", "open_browser": True})
  assert launch_json.status_code == 200
  assert launch_json.json()["url"] == "http://127.0.0.1:8772/"


def test_ensure_local_diff_running_reuse_and_spawn(monkeypatch: pytest.MonkeyPatch, tmp_path: Path):
  captured_posts: list[dict] = []

  class _MockLDHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
      if self.path == "/api/meta":
        body = json.dumps({"app": "local-diff-san", "has_active_ui": True}).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        return
      self.send_response(404)
      self.end_headers()

    def do_POST(self):
      if self.path == "/api/compare":
        ln = int(self.headers.get("Content-Length") or "0")
        captured_posts.append(json.loads(self.rfile.read(ln).decode("utf-8")))
        body = json.dumps({"items": []}).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        return
      self.send_response(404)
      self.end_headers()

    def log_message(self, *args):
      return

  httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _MockLDHandler)
  th = threading.Thread(target=httpd.serve_forever, daemon=True)
  th.start()
  try:
    f1 = tmp_path / "a.md"
    f2 = tmp_path / "b.md"
    f1.write_text("a", encoding="utf-8")
    f2.write_text("b", encoding="utf-8")
    with monkeypatch.context() as mp:
      mp.setenv("DIFF_SAN_SERVER_REGISTRY_DIR", str(tmp_path / "reg_ld"))
      url = server.ensure_local_diff_running([str(f1), str(f2)], default_port=httpd.server_address[1])
      assert url == f"http://127.0.0.1:{httpd.server_address[1]}/"
      assert captured_posts and captured_posts[0]["mode"] == "git_head"
      assert captured_posts[0]["paths"] == [os.path.normpath(f1), os.path.normpath(f2)]

      # Test open_browser=True on already-running server focuses/launches dedicated window rather than passing open_browser_if_idle=True
      focused_urls: list[str] = []
      url_focus = server.ensure_local_diff_running(
        [str(f1)],
        open_browser=True,
        default_port=httpd.server_address[1],
        focus_browser_fn=lambda u: focused_urls.append(u),
      )
      assert url_focus == url
      import time as _t
      deadline_f = _t.monotonic() + 2.0
      while not focused_urls and _t.monotonic() < deadline_f:
        _t.sleep(0.02)
      assert focused_urls == [url]
      assert captured_posts[-1]["open_browser_if_idle"] is False

      # Test spawn fallback passes --head when no server is running
      spawned: list[list[str]] = []
      probe_calls = {"n": 0}

      def _fake_probe(app_name, *, default_port, meta_path="/api/meta", timeout=0.8):
        probe_calls["n"] += 1
        return None if probe_calls["n"] == 1 else {"url": f"http://127.0.0.1:{default_port}/", "meta": {"app": "local-diff-san"}}

      mp.setattr(server.local_helpers, "probe_running_server", _fake_probe)
      url2 = server.ensure_local_diff_running(
        [str(f1), str(f2)],
        default_port=18772,
        popen_fn=lambda cmd, **_kw: spawned.append(list(cmd)),
      )
      assert url2 == "http://127.0.0.1:18772/"
      assert spawned and "--head" in spawned[0] and str(f1) in spawned[0] and str(f2) in spawned[0]
  finally:
    httpd.shutdown()
    httpd.server_close()


def test_composite_whole_file_include_saves_target_and_syncs_host(tmp_path: Path):
  repo = tmp_path / "vedAH_yajuH"
  folder = repo / "content" / "taittirIyam" / "sarva-prastutiH" / "05"
  folder.mkdir(parents=True)

  body_23 = (
    "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n"
    "सह᳓ नाव् अवतु ।\n"
    "</details>\n\n"
    "<details><summary>सर्वाष् टीकाः</summary>\n\n"
    "<details><summary>भट्टभास्कर-टीका</summary>\n\nनौ त्वां मां च अवतु ।\n</details>\n"
    "</details>\n"
  )
  target_fp = folder / "23_sahanAvavatu.md"
  target_fp.write_text('+++\ntitle = "२३ सहनाववतु"\n+++\n' + body_23, encoding="utf-8")

  host_fp = folder / "23-32_Ananda.md"
  host_fp.write_text(
    '+++\ntitle = "२३-३२"\n+++\n'
    '<div class="js_include" includetitle="true" newlevelforh1="3" unfilled url="../23_sahanAvavatu/">\n\n'
    '<details open><summary><h3>२३ …{Loading}…</h3></summary>\n' + body_23 + '</details>\n</div>\n\n'
    '<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\nब्रह्म-विद् आप्नोति ।\n</details>\n\n'
    '<details><summary>सर्वाष् टीकाः</summary>\n\n'
    '<details><summary>भट्टभास्कर-टीका</summary>\n\nइयम् आनन्दवल्ली ।\n</details>\n'
    '</details>\n',
    encoding="utf-8",
  )
  _git_init_and_commit(repo)

  client = TestClient(server.create_app(initial_target=str(folder)))
  ws = client.get("/api/workspace").json()
  # Exactly 2 unique units (no duplicate extraction from host_fp's prefill of 23_sahanAvavatu)
  assert len(ws["units"]) == 2
  saha_u = next(u for u in ws["units"] if u["vp_block"]["source_file"] == str(target_fp))
  host_u = next(u for u in ws["units"] if u["vp_block"]["source_file"] == str(host_fp))

  # Save commentary edit on saha_u -> updates 23_sahanAvavatu.md and syncs 23-32_Ananda.md prefill
  saha_c = saha_u["selected_blocks"][0]
  res = client.post(
    "/api/save_block",
    json={"block_id": saha_c["block_id"], "body": "नौ त्वां मां च रक्षतु ।"},
  )
  assert res.status_code == 200 and res.json()["saved"] is True
  assert str(host_fp) in res.json()["refreshed_hosts"]
  assert "नौ त्वां मां च रक्षतु ।" in target_fp.read_text(encoding="utf-8")
  assert "नौ त्वां मां च रक्षतु ।" in host_fp.read_text(encoding="utf-8")

  # Host's own inline block saves cleanly after </div> without touching the prefill
  host_c = host_u["selected_blocks"][0]
  res2 = client.post(
    "/api/save_block",
    json={"block_id": host_c["block_id"], "body": "इयम् आनन्दवल्ली ब्रह्मप्राप्तिफला ।"},
  )
  assert res2.status_code == 200 and res2.json()["saved"] is True
  assert "इयम् आनन्दवल्ली ब्रह्मप्राप्तिफला ।" in host_fp.read_text(encoding="utf-8").split("</div>", 1)[1]


def test_cli_main_suggest_and_html_js_syntax(monkeypatch: pytest.MonkeyPatch, tmp_path: Path):
  root = tmp_path / "vishvAsa"
  cdir = root / "mahAbhAratam" / "content" / "gItA"
  cdir.mkdir(parents=True)
  sample_md = cdir / "01.md"
  sample_md.write_text(
    "+++\ntitle = \"01\"\n+++\n<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\nधर्मक्षेत्रे\n</details>\n",
    encoding="utf-8",
  )

  sugs = server.suggest_targets(str(cdir), vishvasa_root=root)
  assert str(sample_md) in sugs

  with monkeypatch.context() as mp:
    mp.setenv("DIFF_SAN_SERVER_REGISTRY_DIR", str(tmp_path / "reg_ecc"))
    mp.setattr(server.local_helpers, "probe_running_server", lambda *a, **kw: None)
    calls: list[str] = []
    mp.setattr(server.local_helpers, "kill_other_server_instances", lambda **kw: calls.append("kill") or [])
    mp.setattr(server.local_helpers, "find_free_port", lambda p: calls.append("port") or p)
    mp.setattr(server.uvicorn, "run", lambda *a, **kw: calls.append("run"))
    assert server.main([str(sample_md), "-c", "शङ्करः", "--no-browser", "--port", "18774"]) == 0
    assert calls == ["kill", "port", "run"]

  html = server.load_html_template()
  assert "edit-core-comm" in html and "/api/open_local_diff" in html and "</textarea>" in html
  assert ".unit-card {\n    flex: 0 0 auto;" in html
  assert 'id="commChips"' not in html and 'id="layoutSel"' in html and ".editor-cols.stacked" in html
  assert 'id="diffFindBar"' in html and 'id="helpPane"' in html
  assert 'target="_blank"' not in html.split("<div id=\"helpPane\"", 1)[0]

  node_bin = shutil.which("node")
  if node_bin:
    script_start = html.rindex("<script>") + len("<script>")
    script_end = html.rindex("</script>")
    js_code = html[script_start:script_end]
    # Run lightweight Node harness verifying syntax, stacked default, tree files, Ctrl+F, hyphene, conjunct cursor, and dedicated local-diff-san launch
    harness = (
      "const elems = {};\n"
      "const docListeners = {};\n"
      "const winListeners = {};\n"
      "function makeEl(id) { return elems[id] || (elems[id] = { id, value: '', innerHTML: '', textContent: '', title: '', checked: false, style: {}, className: '', disabled: false, classList: { _s: new Set(), add(c){this._s.add(c);}, remove(c){this._s.delete(c);}, toggle(c,on){on===undefined?(this._s.has(c)?this._s.delete(c):this._s.add(c)):(on?this._s.add(c):this._s.delete(c));}, contains(c){return this._s.has(c);} }, addEventListener(){}, querySelectorAll(){ return []; }, querySelector(){ return null; }, focus(){}, select(){}, scrollIntoView(){}, blur(){}, scrollBy(){} }); }\n"
      "globalThis.document = { body: makeEl('body'), documentElement: { style: { setProperty(){} } }, getElementById: id => makeEl(id), querySelectorAll: () => [], querySelector: () => null, addEventListener(e, fn){ docListeners[e] = fn; }, activeElement: null };\n"
      "globalThis.window = { addEventListener(e, fn){ winListeners[e] = fn; }, getSelection: () => ({ toString: () => '' }) };\n"
      "globalThis.CSS = { escape: s => s };\n"
      "globalThis.localStorage = { _d: {}, getItem(k){return this._d[k] ?? null;}, setItem(k,v){this._d[k]=v;}, removeItem(k){delete this._d[k];} };\n"
      "globalThis.getComputedStyle = () => ({ getPropertyValue: () => '23px' });\n"
      "const fetchCalls = [];\n"
      "const sampleWs = {\n"
      "  target_path: '/tmp/01.md', total_units: 1, filtered_total: 1, page: 1, total_pages: 1, has_hyphene: true,\n"
      "  catalog: [{ key: 'शङ्करः › आनन्दगिरिः', role: 'commentary', unit_count: 1 }, { key: 'English › गम्भीरानन्दः', role: 'commentary', unit_count: 1 }],\n"
      "  selected_commentaries: ['शङ्करः › आनन्दगिरिः', 'English › गम्भीरानन्दः'],\n"
      "  file_summaries: [\n"
      "    { file_path: '/tmp/sub/01.md', rel_path: 'r/sub/01.md', file_title: '01', unit_count: 1, dirty_units: 1, git_xy: ' M' },\n"
      "    { file_path: '/tmp/sub/02.md', rel_path: 'r/sub/02.md', file_title: '02', unit_count: 1, dirty_units: 0, git_xy: 'clean' },\n"
      "  ],\n"
      "  affected_files: [{ file_path: '/tmp/s.md', rel_path: 'r/s.md', git_xy: ' M', edited_in_session: true, synced_in_session: false, local_diff_url: '/api/open_local_diff?path=%2Ftmp%2Fs.md' }],\n"
      "  all_affected_local_diff_url: '/api/open_local_diff?scope=all',\n"
      "  units: [{\n"
      "    unit_id: 'u1', display_file: '/tmp/sub/01.md', display_rel: 'r/sub/01.md', file_title: '01', section_heading: '## 1.1', unit_idx: 0,\n"
      "    vp_block: { block_id: 'vp1', filter_key: 'विश्वास-प्रस्तुतिः', block_title: 'विश्वास-प्रस्तुतिः', source_file: '/tmp/vp.md', source_rel: 'r/vp.md', source_git_xy: ' M', body: 'धर्मक्षेत्रे', orig_sha1: 'a', host_files: ['/tmp/sub/01.md'] },\n"
      "    selected_blocks: [{ block_id: 'c1', filter_key: 'शङ्करः › आनन्दगिरिः', block_title: 'आनन्दगिरिः', source_file: '/tmp/s.md', source_rel: 'r/s.md', source_git_xy: ' M', body: 'तस्माद्भवति', orig_sha1: 'b', host_files: ['/tmp/sub/01.md'] }],\n"
      "    available_keys: ['शङ्करः › आनन्दगिरिः', 'Gemini 3.8 Flash'],\n"
      "  }],\n"
      "};\n"
      "globalThis.fetch = async (url, opts) => {\n"
      "  fetchCalls.push({ url, opts });\n"
      "  if (url === '/api/meta') return { ok: true, json: async () => ({ target_path: '/tmp/01.md', has_comm_override: false, has_hyphene: true, selected_commentaries: ['शङ्करः › आनन्दगिरिः', 'English › गम्भीरानन्दः'] }) };\n"
      "  if (url.startsWith('/api/workspace')) return { ok: true, json: async () => sampleWs };\n"
      "  if (url === '/api/save_block') return { ok: true, json: async () => ({ ok: true, saved: true, source_file: '/tmp/vp.md', affected_files: ['/tmp/vp.md'], local_diff_url: '/api/open_local_diff?path=%2Ftmp%2Fvp.md', orig_sha1: 'x', body: 'new' }) };\n"
      "  if (url === '/api/hyphenate_block') return { ok: true, json: async () => ({ ok: true, block_id: 'c1', body: 'तस्माद् भवति', changed: true }) };\n"
      "  if (url === '/api/launch_local_diff') return { ok: true, json: async () => ({ ok: true, url: 'http://127.0.0.1:8772/' }) };\n"
      "  return { ok: true, json: async () => ({}) };\n"
      "};\n"
      + js_code.replace("\nbootstrap();\n", "\n")
      + "\n(async () => {\n"
      + "  await bootstrap();\n"
      + "  if (!elems.unitsContainer.innerHTML.includes('class=\"editor-cols stacked\"')) throw new Error('Expected stacked layout by default');\n"
      + "  if (!elems.filesList.innerHTML.includes('<details class=\"file-tree-dir file-tree-root\"') || !elems.filesList.innerHTML.includes('r/sub/')) {\n"
      + "    throw new Error('Files sidebar did not render collapsible tree: ' + elems.filesList.innerHTML);\n"
      + "  }\n"
      + "  if (!elems.unitsContainer.innerHTML.includes('hyphenateBlock(')) throw new Error('Expected Hyphenate button when has_hyphene=true');\n"
      + "  if (elems.unitsContainer.innerHTML.includes('target=\"_blank\"') || elems.affectedList.innerHTML.includes('target=\"_blank\"')) {\n"
      + "    throw new Error('local-diff-san links should use launchLocalDiff dedicated container instead of target=_blank');\n"
      + "  }\n"
      + "  await launchLocalDiff({ paths: ['/tmp/vp.md'] });\n"
      + "  const ldCall = fetchCalls.find(c => c.url === '/api/launch_local_diff');\n"
      + "  if (!ldCall || !ldCall.opts.body.includes('\"open_browser\":true')) throw new Error('launchLocalDiff did not pass open_browser:true');\n"
      + "  await hyphenateBlock('c1');\n"
      + "  if (dirtyDrafts['c1'] !== 'तस्माद् भवति') throw new Error('hyphenateBlock did not populate dirty draft');\n"
      + "  // Conjunct halant cursor stepping (स्स -> स्|स)\n"
      + "  if (computeDevanagariConjunctStep('स्स', 3, 'ArrowLeft') !== 2) throw new Error('Expected स्स ArrowLeft 3->2');\n"
      + "  if (computeDevanagariConjunctStep('स्स', 2, 'ArrowLeft') !== null) throw new Error('Expected स्स ArrowLeft 2->native null');\n"
      + "  if (computeDevanagariConjunctStep('स्स', 0, 'ArrowRight') !== 2 || computeDevanagariConjunctStep('स्स', 2, 'ArrowRight') !== 3) throw new Error('Expected स्स ArrowRight 0->2->3');\n"
      + "  if (computeDevanagariConjunctStep('स्सी', 4, 'ArrowLeft') !== 2 || computeDevanagariConjunctStep('स्सी', 2, 'ArrowRight') !== 4) throw new Error('Expected स्सी ArrowLeft/Right stop at 2');\n"
      + "  if (computeDevanagariConjunctStep('स्त्र', 5, 'ArrowLeft') !== 4 || computeDevanagariConjunctStep('स्त्र', 4, 'ArrowLeft') !== 2) {\n"
      + "    throw new Error('Expected स्त्र ArrowLeft 5->4->2');\n"
      + "  }\n"
      + "  if (computeDevanagariConjunctStep('त्', 2, 'ArrowLeft') !== null || computeDevanagariConjunctStep('का', 2, 'ArrowLeft') !== null) {\n"
      + "    throw new Error('Standalone त्/का should use native cursor step');\n"
      + "  }\n"
      + "  // Mock DOM querySelectorAll on unitsContainer for textarea-based Ctrl+F verification\n"
      + "  const fakeTa = Object.assign(makeEl('ta_vp1'), { value: 'धर्मक्षेत्रे कुरुक्षेत्रे धर्मः', dataset: { blockId: 'vp1' }, tagName: 'TEXTAREA', setSelectionRange(s, e){ this.selectionStart = s; this.selectionEnd = e; } });\n"
      + "  const fakeCard = Object.assign(makeEl('card0'), { dataset: { unitIdx: '0' }, querySelectorAll: sel => sel.includes('textarea') ? [fakeTa] : [] });\n"
      + "  elems.unitsContainer.querySelectorAll = sel => sel.includes('.unit-card') ? [fakeCard] : [];\n"
      + "  runDiffFind('धर्म');\n"
      + "  if (elems.diffFindCount.textContent !== '1 / 2' || fakeTa.selectionStart !== 0 || fakeTa.selectionEnd !== 4) {\n"
      + "    throw new Error('Ctrl+F first match failed: ' + elems.diffFindCount.textContent);\n"
      + "  }\n"
      + "  stepDiffFind(1);\n"
      + "  if (elems.diffFindCount.textContent !== '2 / 2' || fakeTa.selectionStart !== 26) {\n"
      + "    throw new Error('Ctrl+F step next failed: ' + elems.diffFindCount.textContent + ' start=' + fakeTa.selectionStart);\n"
      + "  }\n"
      + "  closeDiffFindBar();\n"
      + "  if (elems.diffFindCount.textContent !== '') throw new Error('closeDiffFindBar did not clear count');\n"
      + "  // Toggle help pane and layout via shortcuts\n"
      + "  docListeners.keydown({ key: '?', ctrlKey: false, altKey: false, metaKey: false, shiftKey: false, preventDefault(){} });\n"
      + "  if (elems.helpPane.style.display !== 'flex') throw new Error('? shortcut did not open helpPane');\n"
      + "  if (!elems.commPopoverList.innerHTML.includes('draggable=\"true\"')) throw new Error('Dropdown rows missing draggable=true');\n"
      + "  if (elems.commPickerBtn.textContent !== 'Commentaries (2) ▾') throw new Error('Unexpected btn text: ' + elems.commPickerBtn.textContent);\n"
      + "  reorderCommDrag('English › गम्भीरानन्दः', 'शङ्करः › आनन्दगिरिः', false);\n"
      + "  if (JSON.stringify(selectedComms) !== JSON.stringify(['English › गम्भीरानन्दः', 'शङ्करः › आनन्दगिरिः'])) throw new Error('Drag reorder failed: ' + JSON.stringify(selectedComms));\n"
      + "  elems.layoutSel.value = 'side'; onLayoutChange();\n"
      + "  if (layoutMode !== 'side' || localStorage.getItem('ecc_layout_mode') !== 'side') throw new Error('onLayoutChange failed');\n"
      + "  if (!elems.unitsContainer.innerHTML.includes('/api/open_local_diff?path=')) throw new Error('Missing unit local-diff-san link');\n"
      + "  if (!elems.affectedList.innerHTML.includes('local-diff-san ↗')) throw new Error('Missing affected local-diff-san link');\n"
      + "  if (!elems.unitsContainer.innerHTML.includes('1 of 2 selected in this unit') || !elems.unitsContainer.innerHTML.includes('+ Gemini 3.8 Flash')) {\n"
      + "    throw new Error('Missing per-unit commentary availability bar: ' + elems.unitsContainer.innerHTML);\n"
      + "  }\n"
      + "  // Verify out-of-order fetchWorkspace responses never clobber a newer multi-select response\n"
      + "  let resolveSlow = null;\n"
      + "  const origFetch = globalThis.fetch;\n"
      + "  let raceN = 0;\n"
      + "  globalThis.fetch = async (url, opts) => {\n"
      + "    raceN += 1;\n"
      + "    if (raceN === 1) {\n"
      + "      return new Promise(res => { resolveSlow = () => res({ ok: true, json: async () => ({ ...sampleWs, selected_commentaries: ['शङ्करः › आनन्दगिरिः'] }) }); });\n"
      + "    }\n"
      + "    return { ok: true, json: async () => ({ ...sampleWs, selected_commentaries: ['शङ्करः › आनन्दगिरिः', 'English › गम्भीरानन्दः'] }) };\n"
      + "  };\n"
      + "  const pSlow = fetchWorkspace(1);\n"
      + "  const pFast = fetchWorkspace(1);\n"
      + "  await pFast;\n"
      + "  if (resolveSlow) resolveSlow();\n"
      + "  await pSlow;\n"
      + "  globalThis.fetch = origFetch;\n"
      + "  if (workspaceData.selected_commentaries.length !== 2) {\n"
      + "    throw new Error('Stale fetchWorkspace response clobbered newer workspaceData: ' + JSON.stringify(workspaceData.selected_commentaries));\n"
      + "  }\n"
      + "  dirtyDrafts['vp1'] = 'edited vp';\n"
      + "  await saveOneBlock('vp1');\n"
      + "  if (!fetchCalls.some(c => c.url === '/api/save_block')) throw new Error('saveOneBlock did not POST /api/save_block');\n"
      + "  console.log('UI_HARNESS_OK');\n"
      + "})().catch(e => { console.error(e); process.exit(1); });\n"
    )
    js_path = tmp_path / "harness.mjs"
    js_path.write_text(harness, encoding="utf-8")
    proc = subprocess.run([node_bin, str(js_path)], capture_output=True, text=True, check=False)
    assert proc.returncode == 0 and "UI_HARNESS_OK" in proc.stdout, proc.stderr + proc.stdout


def test_hyphenate_block_endpoint(monkeypatch: pytest.MonkeyPatch, tmp_path: Path):
  md_file = tmp_path / "01.md"
  md_file.write_text(
    "+++\ntitle = \"01\"\n+++\n<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\nधर्मक्षेत्रे\n</details>\n",
    encoding="utf-8",
  )
  app = server.create_app(initial_target=str(md_file))
  client = TestClient(app)
  bid = client.get("/api/workspace").json()["units"][0]["vp_block"]["block_id"]

  # Simulated environment without local hyphene
  monkeypatch.setattr(server, "is_hyphene_available", lambda: False)
  assert client.get("/api/meta").json()["has_hyphene"] is False
  assert client.get("/api/workspace").json()["has_hyphene"] is False

  # Simulated environment with local hyphene
  import types, sys as _sys
  fake_mod = types.ModuleType("doc_curation.sanskrit.hyphenator")
  fake_mod.hyphene = lambda text, clause_newlines=False: text.replace("तस्माद्भवति", "तस्माद् भवति")
  fake_mod.is_neural_hyphenator_available = lambda: True
  monkeypatch.setitem(_sys.modules, "doc_curation.sanskrit.hyphenator", fake_mod)
  monkeypatch.setattr(server, "is_hyphene_available", lambda: True)
  assert client.get("/api/meta").json()["has_hyphene"] is True

  resp = client.post("/api/hyphenate_block", json={"block_id": bid, "body": "तस्माद्भवति"})
  assert resp.status_code == 200
  assert resp.json()["body"] == "तस्माद् भवति" and resp.json()["changed"] is True
  assert client.post("/api/hyphenate_block", json={"block_id": "missing", "body": "x"}).status_code == 404


def test_heading_boundary_pratika_and_avatarika_attachment(tmp_path: Path):
  repo = tmp_path / "vedAH_yajuH"
  host_dir = repo / "content" / "taittirIyam" / "sarva-prastutiH" / "4" / "4"
  host_dir.mkdir(parents=True)
  static_dir = repo / "static" / "taittirIyam" / "sarvASh_TIkAH" / "4" / "4"
  static_dir.mkdir(parents=True)

  tika_aditi = static_dir / "15_aditi.md"
  tika_aditi.write_text(
    '+++\ntitle = "15"\n+++\n'
    '<details><summary>Keith</summary>\n\nProp of the sky.\n</details>\n\n'
    '<details><summary>सायण-टीका</summary>\n\nअदितिर् अखण्डनीया।\n</details>\n',
    encoding="utf-8",
  )
  tika_vaish = static_dir / "16_vaishvanara.md"
  tika_vaish.write_text(
    '+++\ntitle = "16"\n+++\n'
    '<details><summary>Keith</summary>\n\nLet Vaisvanara with succour for us.\n</details>\n',
    encoding="utf-8",
  )
  tika_apo = static_dir / "17_apo.md"
  tika_apo.write_text(
    '+++\ntitle = "17"\n+++\n'
    '<details><summary>Keith</summary>\n\nO ye divine waters.\n</details>\n',
    encoding="utf-8",
  )

  md_file = host_dir / "12.md"
  md_file.write_text(
    '+++\ntitle = "१२"\n+++\n\n'
    '<details><summary>सर्वा अवतारिकाः</summary>\n'
    '<details><summary>विस्तारः (द्रष्टुं नोद्यम्)</summary>\n\nविश्वेदेवा ऋषयः\n</details>\n'
    '</details>\n\n'
    '## अदितिः\n'
    '<details><summary>सर्वा अवतारिकाः</summary>\n'
    '<details><summary>सायणोक्त-विनियोगः</summary>\n\nध्रुवा दिशाम्।\n</details>\n'
    '</details>\n\n'
    '<details open><summary>विश्वास-प्रस्तुतिः - ऋक्</summary>\n\nध्रुवा दिशाव्ँ विष्णु-पत्नी।\n</details>\n\n'
    '<details><summary>सर्वाष् टीकाः</summary>\n'
    '<details><summary>Keith</summary>\n\nThe firm among the quarters.\n</details>\n'
    '</details>\n\n'
    '<details><summary>सर्वा अवतारिकाः</summary>\n'
    '<details><summary>सायणोक्त-विनियोगः</summary>\n\nतत्रैव याज्यामाह— विष्टम्भो दिव इति।\n</details>\n'
    '</details>\n\n'
    '<details open><summary>विश्वास-प्रस्तुतिः - ऋक्</summary>\n\nविष्टम्भो दिवो धरुणः पृथिव्याः।\n</details>\n\n'
    '<div class="js_include" title="सर्वाष् टीकाः" unfilled url="/vedAH_yajuH/taittirIyam/sarvASh_TIkAH/4/4/15_aditi.md">\n'
    '<details open><summary><h4>सर्वाष् टीकाः …{Loading}…</h4></summary></details>\n'
    '</div>\n\n'
    '## वैश्वानरः\n'
    '<details><summary>सर्वा अवतारिकाः</summary>\n'
    '<details><summary>सायणोक्त-विनियोगः</summary>\n\nअथाग्नये वैश्वानराय प्रतीके दर्शयति।\n</details>\n'
    '</details>\n\n'
    '<details><summary>सर्वाष् टीकाः</summary>\n'
    '<details><summary>मूलम्</summary>\n\nवैश्वानरो न ऊत्या पृष्टो दिवि।\n</details>\n'
    '<details><summary>Keith</summary>\n\nVaisvanara to our help. Present in the sky.\n</details>\n'
    '</details>\n\n'
    '<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\nवैश्वानरो न ऊत्या प्र यातु।\n</details>\n\n'
    '<div class="js_include" title="सर्वाष् टीकाः" unfilled url="/vedAH_yajuH/taittirIyam/sarvASh_TIkAH/4/4/16_vaishvanara.md">\n'
    '<details open><summary><h4>सर्वाष् टीकाः …{Loading}…</h4></summary></details>\n'
    '</div>\n\n'
    '## आपः\n'
    '<details><summary>सर्वा अवतारिकाः</summary>\n'
    '<details><summary>मूलम् (संयुक्तम्)</summary>\n\nआपो देवीर् संयुक्तम्।\n</details>\n'
    '</details>\n\n'
    '<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\nआपो देवीर् बृहतीः।\n</details>\n\n'
    '<details><summary>सर्वा अवतारिकाः</summary>\n'
    '<details><summary>भास्करोक्त-विनियोगः</summary>\n\nस्रुचा पञ्चमीं जुहोति।\n</details>\n'
    '</details>\n\n'
    '<div class="js_include" title="सर्वाष् टीकाः" unfilled url="/vedAH_yajuH/taittirIyam/sarvASh_TIkAH/4/4/17_apo.md">\n'
    '<details open><summary><h4>सर्वाष् टीकाः …{Loading}…</h4></summary></details>\n'
    '</div>\n',
    encoding="utf-8",
  )

  data = core.scan_target(str(md_file))
  units = data["units"]
  # 5 units: Aditi #1, Aditi #2 (विष्टम्भो), Vaisvanara pratika (standalone), Vaisvanara full, Apah
  assert len(units) == 5

  # Wrapper सर्वा अवतारिकाः classifies children as avatarika
  cat_roles = {c["key"]: c["role"] for c in data["catalog"]}
  assert cat_roles["विस्तारः (द्रष्टुं नोद्यम्)"] == "avatarika"

  # Unit #2 (विष्टम्भो दिवो) gets its own same-heading avatārikā and ONLY its own Keith (no Vaisvanara leak!)
  u_aditi2 = units[1]
  assert u_aditi2.section_heading == "## अदितिः"
  assert u_aditi2.vp_block and "विष्टम्भो दिवो" in u_aditi2.vp_block.body
  aditi2_keiths = [b.body for b in u_aditi2.other_blocks if b.filter_key == "Keith"]
  assert aditi2_keiths == ["Prop of the sky."]
  aditi2_avs = [b.body for b in u_aditi2.other_blocks if b.filter_key == "सायणोक्त-विनियोगः"]
  assert aditi2_avs == ["तत्रैव याज्यामाह— विष्टम्भो दिव इति।"]

  # Unit #3 (Vaisvanara pratīka) is isolated as its own standalone unit under ## वैश्वानरः
  u_pratika = units[2]
  assert u_pratika.section_heading == "## वैश्वानरः"
  assert u_pratika.vp_block is None
  assert [b.body for b in u_pratika.other_blocks if b.filter_key == "Keith"] == ["Vaisvanara to our help. Present in the sky."]

  # Unit #4 (Vaisvanara full mantra) has only its own Keith
  u_vaish = units[3]
  assert u_vaish.section_heading == "## वैश्वानरः"
  assert u_vaish.vp_block and "वैश्वानरो न ऊत्या" in u_vaish.vp_block.body
  assert [b.body for b in u_vaish.other_blocks if b.filter_key == "Keith"] == ["Let Vaisvanara with succour for us."]

  # Unit #5 (Apah) keeps pre-VP avatārikā, mid-VP-tika avatārikā, and its post-VP सर्वाष् टीकाः together
  u_apo = units[4]
  assert u_apo.section_heading == "## आपः"
  assert [b.body for b in u_apo.other_blocks if b.filter_key == "Keith"] == ["O ye divine waters."]
  assert any(b.filter_key == "भास्करोक्त-विनियोगः" for b in u_apo.other_blocks)
  assert any(b.filter_key == "मूलम् (संयुक्तम्)" for b in u_apo.other_blocks)
